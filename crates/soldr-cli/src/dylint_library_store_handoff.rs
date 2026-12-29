//! Give each Dylint check its own copy of the lint libraries (soldr#5338).
//!
//! One `cargo dylint` run first builds and publishes the lint libraries into
//! the shared store entry, then runs `cargo check`, whose drivers load them.
//! The per-key lease must cover the first part (soldr#4488). Holding it for
//! the second part made every pass on the same libraries wait for the previous
//! pass to finish its whole check, and a lint run has one pass per target.
//!
//! The hand-off ends the lease when the check starts:
//!
//! 1. The entrypoint front door keeps the lease and passes a signal path to
//!    `cargo-dylint` ([`LeaseHandoff::start`]).
//! 2. `cargo-dylint` builds every library, then starts `cargo check` through
//!    Soldr's shim with `DYLINT_LIBS`. That nested front door copies the
//!    libraries to `<root>/dylint/published/<content hash>/`, points
//!    `DYLINT_LIBS` at the copies and writes the signal ([`take_over`]). The
//!    lease is still held, so the copies are the libraries this run built.
//! 3. The entrypoint sees the signal and drops the lease.
//!
//! A later publisher can then rewrite the store entry, even from different
//! lint sources, without touching what this check loads. When any step does
//! not happen, no signal is written and the lease is held for the whole run.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::mpsc::{Receiver, SyncSender};
use std::time::Duration;

use kernal_api::hash::Sha256Hasher;

use super::{freshness, gc, hash_input, LibraryStoreKeyLease};
use crate::core::{CommandEnvExt as _, EnvKey};
use crate::platform::wait::{self, WaitError};

/// Library copies kept for reuse. Copies in use are always kept.
const KEEP_PUBLISHED: usize = 8;
const LAST_USED: &str = ".last-used";
const SIGNAL_CHECK_INTERVAL: Duration = Duration::from_millis(50);
const EXCLUSIVE_STORE_FILE: &str = "exclusive-store";

/// Holds a [`LibraryStoreKeyLease`] until the check has its own libraries.
pub(crate) struct LeaseHandoff {
    stop: Option<SyncSender<()>>,
    watcher: Option<std::thread::JoinHandle<()>>,
    _signal_dir: Option<kernal_api::fs::TemporaryDirectory>,
}

impl LeaseHandoff {
    /// Watch `lease` and tell `command` (the `cargo dylint` child) where to
    /// signal. Without a signal path the lease lasts as long as the hand-off.
    pub(crate) fn start(lease: LibraryStoreKeyLease, command: &mut Command) -> Self {
        let signal_dir = kernal_api::fs::TemporaryDirectory::new().ok();
        let signal = signal_dir.as_ref().map(|dir| dir.path().join("published"));
        let exclusive_store = if lease.is_exclusive() {
            signal_dir.as_ref().and_then(|dir| {
                let path = dir.path().join(EXCLUSIVE_STORE_FILE);
                let canonical = lease
                    .store_path()
                    .canonicalize()
                    .unwrap_or_else(|_| lease.store_path().to_path_buf());
                std::fs::write(&path, canonical.to_string_lossy().as_bytes())
                    .ok()
                    .map(|()| path)
            })
        } else {
            None
        };
        match &signal {
            Some(path) => command.env_key(EnvKey::SoldrDylintLibraryHandoff, path),
            None => command.env_remove_key(EnvKey::SoldrDylintLibraryHandoff),
        };
        let (stop, stopped) = std::sync::mpsc::sync_channel(1);
        let watcher = std::thread::spawn(move || {
            hold_until_taken_over(
                lease,
                signal.as_deref(),
                exclusive_store.as_deref(),
                &stopped,
            );
        });
        Self {
            stop: Some(stop),
            watcher: Some(watcher),
            _signal_dir: signal_dir,
        }
    }
}

impl Drop for LeaseHandoff {
    fn drop(&mut self) {
        // Disconnecting ends the watcher, which drops a lease still held.
        drop(self.stop.take());
        if let Some(watcher) = self.watcher.take() {
            if let Err((_, error)) = wait::join_for(watcher, wait::HELPER_JOIN) {
                eprintln!("soldr: the Dylint library hand-off did not stop in time: {error}");
            }
        }
    }
}

fn hold_until_taken_over(
    mut lease: LibraryStoreKeyLease,
    signal: Option<&Path>,
    exclusive_store: Option<&Path>,
    stopped: &Receiver<()>,
) {
    let mut verified_handoff: Option<freshness::BuildSucceededWitness> = None;
    while matches!(
        wait::recv_for(stopped, SIGNAL_CHECK_INTERVAL),
        Err(WaitError::TimedOut(_))
    ) {
        // Libraries for several toolchains are checked one toolchain at a
        // time. A signal for only some of them must not end the lease.
        let copied = signal
            .and_then(|path| std::fs::read_to_string(path).ok())
            .and_then(|count| count.trim().parse::<usize>().ok());
        if let Some(copied) = copied {
            if let Some(witness) =
                freshness::BuildSucceededWitness::from_verified_handoff(copied, lease.libraries)
            {
                verified_handoff = Some(witness);
                break;
            }
        }
    }
    // ADV5-05: commit pending freshness stamps ONLY when the verified hand-off
    // proved all expected libraries were built, validated, and copied into
    // `published/`. Failed, aborted, or SIGKILL'd builds drop the lease without
    // ever writing `.soldr-source-digest-*`.
    if let Some(witness) = verified_handoff {
        let _ = lease.commit_freshness(&witness);
    }
    if let Some(path) = exclusive_store {
        let _ = std::fs::remove_file(path);
    }
    drop(lease);
}

/// Whether this process's parent `soldr cargo dylint` entrypoint currently
/// holds an exclusive per-store lock for `canonical_store` via [`LeaseHandoff`]
/// (soldr#5667).
///
/// When `true`, nested `cargo build` children are already serialized under the
/// parent's exclusive lock and must not re-acquire the same `flock` (which
/// would self-deadlock). They still acquire a dedicated nested-build sub-lock
/// (`gc::lock_nested_build`) to serialize concurrent nested builds under the
/// same parent (`ADV5-04`). When `false` (standalone nested build, `--no-build`
/// shared parent, or after hand-off), the nested build acquires its own
/// exclusive per-store lock across reconcile + build + post-build digest stamp.
pub(super) fn parent_holds_exclusive_store_lock(canonical_store: &Path) -> bool {
    let Some(signal) = EnvKey::SoldrDylintLibraryHandoff.get_os() else {
        return false;
    };
    let Some(signal_dir) = Path::new(&signal).parent() else {
        return false;
    };
    let Ok(recorded) = std::fs::read_to_string(signal_dir.join(EXCLUSIVE_STORE_FILE)) else {
        return false;
    };
    let recorded_path = Path::new(recorded.trim());
    recorded_path == canonical_store
        || recorded_path.canonicalize().ok().as_deref() == Some(canonical_store)
}

/// Library copies one check loads. They are not pruned while this lives.
pub(crate) struct PublishedLibraries {
    _lease: gc::SharedKeyLock,
    libraries: Vec<PathBuf>,
}

/// In a nested `cargo check` or `cargo fix` started by `cargo-dylint`, copy
/// the libraries it is about to load and signal the entrypoint. `None` leaves
/// `DYLINT_LIBS` and the entrypoint's lease as they are.
pub(crate) fn take_over(
    paths: &crate::core::SoldrPaths,
    args: &[String],
    command: &mut Command,
) -> Option<PublishedLibraries> {
    command.env_remove_key(EnvKey::SoldrDylintLibraryHandoff);
    let signal = PathBuf::from(EnvKey::SoldrDylintLibraryHandoff.get_os()?);
    if !matches!(
        soldr_core::cargo_args::first_cargo_subcommand(args),
        Some("check" | "fix")
    ) {
        return None;
    }
    let libraries: Vec<PathBuf> = serde_json::from_str(&EnvKey::DylintLibs.var().ok()?).ok()?;
    let root = paths.root.join("dylint").join("published");
    let (published, encoded) = match publish(&root, &libraries).and_then(|published| {
        let encoded = serde_json::to_string(&published.libraries)?;
        Ok((published, encoded))
    }) {
        Ok(ready) => ready,
        Err(error) => {
            eprintln!(
                "soldr: could not copy the Dylint libraries for this check ({error}); \
                 checks sharing them wait until it finishes"
            );
            return None;
        }
    };
    command.env_key(EnvKey::DylintLibs, encoded);
    if let Err(error) = announce(&signal, published.libraries.len()) {
        eprintln!(
            "soldr: could not release the Dylint library store ({error}); \
             checks sharing it wait until this one finishes"
        );
    }
    Some(published)
}

/// Write the signal in one step, so the watcher never reads half a number.
fn announce(signal: &Path, libraries: usize) -> std::io::Result<()> {
    let staged = signal.with_extension("staged");
    std::fs::write(&staged, libraries.to_string())?;
    std::fs::rename(staged, signal)
}

/// Copy `libraries` to `<root>/<content hash>/`, or reuse that copy.
///
/// The same libraries always get the same paths, so Cargo's record of
/// `DYLINT_LIBS` changes only when a library's content does.
fn publish(root: &Path, libraries: &[PathBuf]) -> std::io::Result<PublishedLibraries> {
    let mut hasher = Sha256Hasher::new();
    let mut contents = std::collections::BTreeMap::new();
    for library in libraries {
        let name = library
            .file_name()
            .ok_or_else(|| std::io::Error::other("a Dylint library has no file name"))?;
        let bytes = std::fs::read(library)?;
        // soldr#5656: never cache a symbol-less stub dylib into `<root>/dylint/published/`.
        let _validated = crate::core::ValidatedDylintLibrary::validate_bytes(library, &bytes)
            .map_err(std::io::Error::other)?;
        hash_input(&mut hasher, name.as_encoded_bytes(), &bytes);
        if contents.insert(name.to_owned(), bytes).is_some() {
            return Err(std::io::Error::other(format!(
                "two Dylint libraries are named {}",
                name.to_string_lossy()
            )));
        }
    }
    let digest = hasher.finalize().to_hex();
    let entry = root.join(&digest[..32]);
    std::fs::create_dir_all(root)?;
    // Taken before looking at the entry: prune removes only unlocked entries.
    let lease = gc::lock_key_shared(&entry)?;
    if !entry.is_dir() {
        let staging = kernal_api::fs::TemporaryDirectory::in_directory(root, ".staging-")?;
        for (name, bytes) in &contents {
            std::fs::write(staging.path().join(name), bytes)?;
        }
        if let Err(error) = std::fs::rename(staging.path(), &entry) {
            // Another check may have published the same bytes meanwhile.
            if !entry.is_dir() {
                return Err(error);
            }
        }
    }
    std::fs::write(entry.join(LAST_USED), [])?;
    prune(root);
    Ok(PublishedLibraries {
        _lease: lease,
        libraries: contents.keys().map(|name| entry.join(name)).collect(),
    })
}

/// Remove all but the [`KEEP_PUBLISHED`] most recent entries and the entries
/// a running check holds. Best effort: a leftover copy is only disk space.
fn prune(root: &Path) {
    let mut entries: Vec<_> = std::fs::read_dir(root)
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let used = entry.path().join(LAST_USED).metadata().ok()?;
            Some((used.modified().ok()?, entry.path()))
        })
        .collect();
    entries.sort_by(|a, b| b.cmp(a));
    for (_, entry) in entries.into_iter().skip(KEEP_PUBLISHED) {
        if let Ok(Some(_lock)) = gc::try_lock_key(&entry) {
            let _ = crate::cache_lib::artifact_lease::remove_dir_all_exclusive(&entry);
        }
    }
}

#[cfg(test)]
#[path = "dylint_library_store_handoff_tests.rs"]
mod tests;
