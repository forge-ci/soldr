//! One-shot migration scrubbing pre-#1149 raw environment entries from
//! embedded zccache compile journals (soldr#3174).

use super::embedded_version_root;
use crate::core::SoldrPaths;

/// Name of the marker recording that [`scrub_existing_compile_journals`] has
/// already run against this logs directory.
///
/// The trailing version is the re-trigger mechanism: bump it and every store
/// scrubs once more. Lives beside the journals, so a wiped or
/// zccache-version-rotated store correctly loses it and re-scrubs.
pub(super) const JOURNAL_SCRUB_MARKER: &str = ".compile-journal-scrub-v1";

/// Remove pre-#1149 raw environment values from live and rotated journals
/// before zccache opens the current writer. Invalid legacy lines are dropped
/// closed because retaining an unparseable line could retain a credential.
///
/// # Runs once per store, not once per daemon start (soldr#3174)
///
/// This is a **migration**, and it was running unconditionally on every daemon
/// start: reading every journal into memory, `serde_json`-parsing and
/// re-serializing every line, and rewriting every file. The cost grows with
/// the journal, which grows with use, so it got quietly worse forever.
///
/// The soldr#3163 bringup breadcrumbs measured it at **73.6 s of a 77.6 s
/// daemon cold start** on the Linux gate — 95% of the phase, and on the
/// critical path (the gate's broker-handoff step ends the same second the
/// daemon reports ready). soldr#3174 had guessed the time was in zccache's own
/// start; the sub-phase split showed zccache at 3.8 s and this at 73.6 s.
///
/// A marker makes it run once. That is sound because the thing being migrated
/// cannot come back: #1149 fixed the *writer*, so every line appended since is
/// already sanitized, and rotation only ever derives `compile_journal.jsonl.N`
/// from a file this function already cleaned. Only a store written by a
/// pre-#1149 soldr has anything to scrub, and such a store has no marker.
pub(super) fn scrub_existing_compile_journals(paths: &SoldrPaths) -> std::io::Result<()> {
    let logs = embedded_version_root(paths).join("logs");
    match std::fs::symlink_metadata(&logs) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
        Ok(_) => crate::cache_lib::path_safety::validate_owned_directory(&paths.root, &logs)?,
    }
    let marker = logs.join(JOURNAL_SCRUB_MARKER);
    if marker.exists() {
        return Ok(());
    }
    scrub_journal_files(&logs)?;
    // Best effort: a store that cannot record the marker re-scrubs next start,
    // which is the old behaviour and is correct, just slow. Failing startup
    // over an unwritable marker would be strictly worse.
    let _ = std::fs::write(&marker, b"soldr#3174\n");
    Ok(())
}

/// The scrub itself, split out so the marker check above reads as one thought.
fn scrub_journal_files(logs: &std::path::Path) -> std::io::Result<()> {
    for entry in std::fs::read_dir(logs)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if name != "compile_journal.jsonl" && !name.starts_with("compile_journal.jsonl.") {
            continue;
        }
        let metadata = std::fs::symlink_metadata(entry.path())?;
        if !metadata.is_file() || crate::cache_lib::path_safety::is_link_or_reparse(&metadata) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("unsafe compile journal path: {}", entry.path().display()),
            ));
        }
        scrub_compile_journal_file(&entry.path())?;
    }
    Ok(())
}

fn scrub_compile_journal_file(path: &std::path::Path) -> std::io::Result<()> {
    let body = std::fs::read_to_string(path)?;
    let mut sanitized = String::new();
    for line in body.lines() {
        let Ok(mut value) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        let Some(object) = value.as_object_mut() else {
            continue;
        };
        if let Some(raw_env) = object.remove("env") {
            if let Ok(env) = serde_json::from_value::<Vec<(String, String)>>(raw_env) {
                if let Some(env) = zccache::daemon::compile_journal::sanitize_journal_env(Some(env))
                {
                    object.insert(
                        "env".to_string(),
                        serde_json::to_value(env).map_err(std::io::Error::other)?,
                    );
                }
            }
        }
        sanitized.push_str(&serde_json::to_string(&value).map_err(std::io::Error::other)?);
        sanitized.push('\n');
    }
    let temp = path.with_extension(format!("scrub-{}.tmp", std::process::id()));
    std::fs::write(&temp, sanitized)?;
    if let Err(error) = std::fs::rename(&temp, path) {
        if path.exists() {
            std::fs::remove_file(path)?;
            std::fs::rename(&temp, path)?;
        } else {
            return Err(error);
        }
    }
    Ok(())
}
