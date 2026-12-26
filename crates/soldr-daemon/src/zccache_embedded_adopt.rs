//! Adopt a previous daemon generation's compiler store (soldr#3568 follow-up).
//!
//! Each daemon image owns a private store, `daemon-state/embedded-v1-<route>`,
//! and the route name follows the image hash. A new soldr image therefore
//! started with an empty store even when the previous generation's store sat
//! beside it, idle: every soldr upgrade discarded the cache, and CI's Tier-2
//! `zccache-unit` restore, which brings back the previous commit's generation,
//! served 0 hits (full CI run 39980588657: 0 HIT on every ci-test stage).
//!
//! A generation whose store does not exist yet takes over the largest idle
//! sibling store of the same zccache version. "Idle" means no live daemon
//! holds its writer lock, and the lock is held across the rename so no daemon
//! can claim the store mid-move. The store is content-addressed and every
//! entry is keyed by its compiler identity, so reusing it across soldr images
//! is as safe as one generation reusing its own store across restarts.
//!
//! Only a store of the same image *lineage* is adopted: one created by a
//! daemon whose image came from the same source path. CI runs two soldrs
//! against one root -- the released bootstrap and the source build -- and
//! adopting by size alone let the source daemon take the bootstrap's store
//! each run: the bootstrap then started empty, and the source daemon served
//! the bootstrap's contexts, so both lanes missed every unit (soldr#3882).

use super::*;
use kernal_api::log::tracing;

/// The daemon image's lineage label ([`image_lineage`]), set by the broker's
/// service definition.
pub const SOLDR_DAEMON_IMAGE_SOURCE_ENV_VAR: &str = "SOLDR_DAEMON_IMAGE_SOURCE";

/// Runner directories whose absolute location differs per runner slot
/// (soldr#4619). A daemon image below one of them is recorded relative to it,
/// so the same build in slot 9 and slot 26 shares one lineage.
pub const SLOT_ANCHOR_ENV_VARS: [&str; 5] = [
    "RUNNER_TEMP",
    "RUNNER_TOOL_CACHE",
    "GITHUB_WORKSPACE",
    "RUNNER_WORKSPACE",
    "HOME",
];

/// The lineage label for a daemon image at `binary` (soldr#4619).
///
/// soldr#3882 keyed lineage on the image's raw path so CI's bootstrap soldr
/// and its source-built driver never adopt each other's store. On a forge
/// Dell that path also carries the runner slot (`.../s9/_work/_temp/...`), so
/// a store recorded in one slot was never adopted in another. The longest
/// anchor directory containing the image is replaced by `${NAME}`; the rest
/// of the path still tells the bootstrap and the source build apart. An
/// image under no anchor keeps its raw path.
pub fn image_lineage(binary: &std::path::Path, anchors: &[(&str, std::path::PathBuf)]) -> String {
    let best = anchors
        .iter()
        .filter(|(_, dir)| !dir.as_os_str().is_empty())
        .filter_map(|(name, dir)| Some((name, dir, binary.strip_prefix(dir).ok()?)))
        .max_by_key(|(_, dir, _)| dir.components().count());
    let Some((name, _, rest)) = best else {
        return binary.display().to_string();
    };
    let rest: Vec<String> = rest
        .components()
        .map(|part| part.as_os_str().to_string_lossy().into_owned())
        .collect();
    format!("${{{name}}}/{}", rest.join("/"))
}

/// [`image_lineage`] with anchors read from this process's environment.
/// Anchors are canonicalized like the image path; one that does not resolve
/// is skipped.
pub fn image_lineage_from_env(binary: &std::path::Path) -> String {
    let anchors: Vec<(&str, std::path::PathBuf)> = SLOT_ANCHOR_ENV_VARS
        .iter()
        .filter_map(|name| {
            let key = crate::core::EnvKey::from_name(name).expect("registered runner anchor");
            let dir = key.get_os().filter(|value| !value.is_empty())?;
            Some((*name, std::fs::canonicalize(dir).ok()?))
        })
        .collect();
    image_lineage(binary, &anchors)
}

/// Store-root file naming the lineage that created the store.
const LINEAGE_FILE: &str = "image-source";

/// Record this daemon's lineage in its store, so a later generation of the
/// same lineage can adopt it. Best effort: a missing marker only means the
/// store is never adopted.
pub(crate) fn record_lineage(stable_root: &std::path::Path, lineage: Option<&str>) {
    let Some(lineage) = lineage else {
        return;
    };
    let marker = stable_root.join(LINEAGE_FILE);
    if std::fs::read_to_string(&marker).is_ok_and(|current| current == lineage) {
        return;
    }
    if let Err(error) = std::fs::write(&marker, lineage) {
        eprintln!(
            "soldr-daemon: could not record store lineage at {}: {error}",
            marker.display()
        );
    }
}

pub(crate) fn adopt_sibling_store(
    paths: &SoldrPaths,
    stable_root: &std::path::Path,
    lineage: Option<&str>,
) -> Result<(), EmbeddedServiceError> {
    adopt_sibling_store_within(&paths.root, stable_root, lineage)
}

pub(crate) fn adopt_sibling_store_within(
    boundary: &std::path::Path,
    stable_root: &std::path::Path,
    lineage: Option<&str>,
) -> Result<(), EmbeddedServiceError> {
    // soldr#3882: every outcome is printed to the daemon's stderr (CI's
    // uploaded daemon-spawn.log). A silent no-op left a 0-hit lane with no
    // way to tell which of these held.
    let Some(lineage) = lineage else {
        eprintln!("soldr-daemon: store adoption off: no {SOLDR_DAEMON_IMAGE_SOURCE_ENV_VAR}");
        return Ok(());
    };
    if stable_root.exists() {
        eprintln!(
            "soldr-daemon: store adoption not needed: {} exists",
            stable_root.display()
        );
        return Ok(());
    }
    let Some(parent) = stable_root.parent().filter(|parent| parent.exists()) else {
        eprintln!(
            "soldr-daemon: store adoption found no store directory beside {}",
            stable_root.display()
        );
        return Ok(());
    };
    let validated_parent =
        crate::cache_lib::path_safety::validate_owned_directory(boundary, parent)?;
    let candidates =
        sibling_stores_largest_first(validated_parent.as_path(), stable_root, lineage)?;
    if candidates.is_empty() {
        eprintln!(
            "soldr-daemon: store adoption found no sibling of lineage {lineage}: {}",
            describe_siblings(parent)
        );
    }
    for sibling in candidates {
        let version_root = sibling.join(zccache::core::config::versioned_subdir());
        let Ok(lock) = zccache::core::cache_root_lock::CacheRootWriterLock::acquire(&version_root)
        else {
            // A live daemon owns it; try the next largest.
            eprintln!(
                "soldr-daemon: store adoption skipped {} (held by a live daemon)",
                sibling.display()
            );
            continue;
        };
        // Windows refuses to rename a directory with an open handle inside;
        // retry after releasing. A daemon that claims the store in between
        // holds its own handle there, so the retry then fails the same way.
        let renamed = std::fs::rename(&sibling, stable_root).or_else(|_| {
            lock.release();
            std::fs::rename(&sibling, stable_root)
        });
        drop(lock);
        match renamed {
            Ok(()) => {
                // soldr#3882: stderr lands in `daemon-spawn.log`, which CI
                // uploads; a tracing record would not.
                eprintln!(
                    "soldr-daemon: adopted sibling store {} as {}",
                    sibling.display(),
                    stable_root.display()
                );
                tracing::info!(
                    from = %sibling.display(),
                    to = %stable_root.display(),
                    "adopted an idle sibling generation's embedded zccache store"
                );
                return Ok(());
            }
            Err(error) => tracing::debug!(
                %error,
                from = %sibling.display(),
                "could not adopt a sibling generation's embedded zccache store"
            ),
        }
    }
    Ok(())
}

/// `name=lineage` for every generation store beside this one, for the
/// no-candidate diagnostic.
fn describe_siblings(parent: &std::path::Path) -> String {
    let Ok(entries) = std::fs::read_dir(parent) else {
        return "unreadable".into();
    };
    let mut seen: Vec<String> = entries
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().to_str()?.to_string();
            let marker = std::fs::read_to_string(entry.path().join(LINEAGE_FILE))
                .unwrap_or_else(|_| "<no marker>".into());
            let index = entry
                .path()
                .join(zccache::core::config::versioned_subdir())
                .join("index.bin");
            let index = std::fs::metadata(index)
                .map(|meta| format!("index={}B", meta.len()))
                .unwrap_or_else(|_| "no index".into());
            Some(format!("{name}={marker} ({index})"))
        })
        .collect();
    seen.sort();
    if seen.is_empty() {
        "none".into()
    } else {
        seen.join(", ")
    }
}

/// Same-lineage sibling generation stores for this zccache version, largest artifact index
/// first: the most to offer. Size, not age, because a store just created by
/// another generation is the newest and the emptiest. Every candidate is
/// returned, not just the largest: in CI the largest is often the bootstrap
/// soldr's own store, still held by its live daemon, while the previous
/// commit's idle store sits right behind it (soldr#3882).
fn sibling_stores_largest_first(
    parent: &std::path::Path,
    stable_root: &std::path::Path,
    lineage: &str,
) -> std::io::Result<Vec<std::path::PathBuf>> {
    let version = zccache::core::config::versioned_subdir();
    let mut stores = Vec::new();
    for entry in std::fs::read_dir(parent)? {
        let path = entry?.path();
        let is_generation = path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| {
                name.starts_with("embedded-v1-")
                    && !name.starts_with(schema::EMBEDDED_SCHEMA_DIR_PREFIX)
            });
        if !is_generation || path == stable_root {
            continue;
        }
        let Ok(metadata) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if !metadata.is_dir() || crate::cache_lib::path_safety::is_link_or_reparse(&metadata) {
            continue;
        }
        if std::fs::read_to_string(path.join(LINEAGE_FILE))
            .ok()
            .as_deref()
            != Some(lineage)
        {
            continue;
        }
        let Ok(index) = std::fs::metadata(path.join(&version).join("index.bin")) else {
            continue;
        };
        stores.push((index.len(), path));
    }
    stores.sort_by_key(|(size, _)| std::cmp::Reverse(*size));
    Ok(stores.into_iter().map(|(_, path)| path).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    const LINEAGE: &str = "/ci/soldr-source-driver/debug/soldr";

    fn store(parent: &std::path::Path, name: &str, index_bytes: usize) -> std::path::PathBuf {
        lineage_store(parent, name, index_bytes, LINEAGE)
    }

    fn lineage_store(
        parent: &std::path::Path,
        name: &str,
        index_bytes: usize,
        lineage: &str,
    ) -> std::path::PathBuf {
        let root = parent.join(name);
        let version = root.join(zccache::core::config::versioned_subdir());
        std::fs::create_dir_all(&version).unwrap();
        std::fs::write(version.join("index.bin"), vec![0_u8; index_bytes]).unwrap();
        record_lineage(&root, Some(lineage));
        root
    }

    fn fixture() -> (
        kernal_api::fs::TemporaryDirectory,
        SoldrPaths,
        std::path::PathBuf,
    ) {
        let temp = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let paths = SoldrPaths::with_root(temp.path().join(".soldr"));
        let parent = paths.cache.join("zccache").join("daemon-state");
        std::fs::create_dir_all(&parent).unwrap();
        (temp, paths, parent)
    }

    /// soldr#4619: the same source-built driver in two Dell runner slots.
    fn slot_anchors(slot: &str) -> Vec<(&'static str, std::path::PathBuf)> {
        let base =
            std::path::PathBuf::from(format!("/var/lib/obs-runner/dyn/forge-ci/{slot}/_work"));
        vec![
            ("RUNNER_TEMP", base.join("_temp")),
            ("RUNNER_TOOL_CACHE", base.join("_tool")),
            ("RUNNER_WORKSPACE", base.join("soldr")),
            ("GITHUB_WORKSPACE", base.join("soldr").join("soldr")),
        ]
    }

    fn source_driver(slot: &str) -> std::path::PathBuf {
        std::path::PathBuf::from(format!(
            "/var/lib/obs-runner/dyn/forge-ci/{slot}/_work/_temp/soldr-source-driver/x86_64-unknown-linux-gnu/debug/soldr"
        ))
    }

    #[test]
    fn the_lineage_does_not_carry_the_runner_slot() {
        let s9 = image_lineage(&source_driver("s9"), &slot_anchors("s9"));
        let s26 = image_lineage(&source_driver("s26"), &slot_anchors("s26"));
        assert_eq!(s9, s26);
        assert_eq!(
            s9,
            "${RUNNER_TEMP}/soldr-source-driver/x86_64-unknown-linux-gnu/debug/soldr"
        );
    }

    #[test]
    fn a_store_recorded_in_one_slot_is_adopted_in_another() {
        let (_temp, paths, parent) = fixture();
        let s9 = image_lineage(&source_driver("s9"), &slot_anchors("s9"));
        lineage_store(&parent, "embedded-v1-soldr-daemon-s9", 700, &s9);
        let s26 = image_lineage(&source_driver("s26"), &slot_anchors("s26"));
        let current = parent.join("embedded-v1-soldr-daemon-s26");
        adopt_sibling_store(&paths, &current, Some(&s26)).unwrap();
        let version = zccache::core::config::versioned_subdir();
        assert_eq!(
            std::fs::metadata(current.join(&version).join("index.bin"))
                .unwrap()
                .len(),
            700
        );
    }

    #[test]
    fn the_bootstrap_store_is_still_not_adopted_by_the_source_driver() {
        let (_temp, paths, parent) = fixture();
        let bootstrap_binary = std::path::PathBuf::from(
            "/var/lib/obs-runner/dyn/forge-ci/s9/_work/_tool/soldr/0.9.66/x64/soldr",
        );
        let bootstrap = image_lineage(&bootstrap_binary, &slot_anchors("s9"));
        let kept = lineage_store(
            &parent,
            "embedded-v1-soldr-daemon-bootstrap",
            900,
            &bootstrap,
        );
        let source = image_lineage(&source_driver("s26"), &slot_anchors("s26"));
        assert_ne!(bootstrap, source);
        let current = parent.join("embedded-v1-soldr-daemon-new");
        adopt_sibling_store(&paths, &current, Some(&source)).unwrap();
        assert!(!current.exists());
        assert!(kept.exists());
    }

    #[test]
    fn the_longest_anchor_wins_and_an_unanchored_image_keeps_its_path() {
        let anchors = vec![
            ("HOME", std::path::PathBuf::from("/home/runner")),
            (
                "RUNNER_TEMP",
                std::path::PathBuf::from("/home/runner/work/_temp"),
            ),
            ("RUNNER_WORKSPACE", std::path::PathBuf::new()),
        ];
        assert_eq!(
            image_lineage(
                std::path::Path::new("/home/runner/work/_temp/d/soldr"),
                &anchors
            ),
            "${RUNNER_TEMP}/d/soldr"
        );
        assert_eq!(
            image_lineage(std::path::Path::new("/opt/soldr/bin/soldr"), &anchors),
            "/opt/soldr/bin/soldr"
        );
    }

    #[test]
    fn a_new_generation_adopts_the_largest_idle_sibling_store() {
        let (_temp, paths, parent) = fixture();
        store(&parent, "embedded-v1-soldr-daemon-old", 900);
        store(&parent, "embedded-v1-soldr-daemon-bootstrap", 10);
        let current = parent.join("embedded-v1-soldr-daemon-new");
        adopt_sibling_store(&paths, &current, Some(LINEAGE)).unwrap();
        let version = zccache::core::config::versioned_subdir();
        assert_eq!(
            std::fs::metadata(current.join(&version).join("index.bin"))
                .unwrap()
                .len(),
            900
        );
        assert!(!parent.join("embedded-v1-soldr-daemon-old").exists());
        assert!(parent.join("embedded-v1-soldr-daemon-bootstrap").exists());
    }

    #[test]
    fn a_store_held_by_a_live_daemon_is_never_adopted() {
        let (_temp, paths, parent) = fixture();
        let live = store(&parent, "embedded-v1-soldr-daemon-live", 900);
        let version_root = live.join(zccache::core::config::versioned_subdir());
        let _held =
            zccache::core::cache_root_lock::CacheRootWriterLock::acquire(&version_root).unwrap();
        let current = parent.join("embedded-v1-soldr-daemon-new");
        adopt_sibling_store(&paths, &current, Some(LINEAGE)).unwrap();
        assert!(!current.exists());
        assert!(live.exists());
    }

    #[test]
    fn a_live_largest_store_does_not_block_adopting_the_next_idle_one() {
        let (_temp, paths, parent) = fixture();
        let live = store(&parent, "embedded-v1-soldr-daemon-bootstrap", 900);
        store(&parent, "embedded-v1-soldr-daemon-previous", 500);
        let version = zccache::core::config::versioned_subdir();
        let _held =
            zccache::core::cache_root_lock::CacheRootWriterLock::acquire(&live.join(&version))
                .unwrap();
        let current = parent.join("embedded-v1-soldr-daemon-new");
        adopt_sibling_store(&paths, &current, Some(LINEAGE)).unwrap();
        assert_eq!(
            std::fs::metadata(current.join(&version).join("index.bin"))
                .unwrap()
                .len(),
            500
        );
        assert!(live.exists());
        assert!(!parent.join("embedded-v1-soldr-daemon-previous").exists());
    }

    #[test]
    fn another_lineages_store_is_never_adopted() {
        let (_temp, paths, parent) = fixture();
        let bootstrap = lineage_store(
            &parent,
            "embedded-v1-soldr-daemon-bootstrap",
            900,
            "/ci/setup-soldr/bin/soldr",
        );
        let previous = store(&parent, "embedded-v1-soldr-daemon-previous", 500);
        let current = parent.join("embedded-v1-soldr-daemon-new");
        adopt_sibling_store(&paths, &current, Some(LINEAGE)).unwrap();
        let version = zccache::core::config::versioned_subdir();
        assert_eq!(
            std::fs::metadata(current.join(&version).join("index.bin"))
                .unwrap()
                .len(),
            500
        );
        assert!(bootstrap.exists());
        assert!(!previous.exists());
    }

    #[test]
    fn a_daemon_without_a_lineage_adopts_nothing() {
        let (_temp, paths, parent) = fixture();
        let old = store(&parent, "embedded-v1-soldr-daemon-old", 900);
        let current = parent.join("embedded-v1-soldr-daemon-new");
        adopt_sibling_store(&paths, &current, None).unwrap();
        assert!(!current.exists());
        assert!(old.exists());
    }

    #[test]
    fn an_existing_store_is_kept() {
        let (_temp, paths, parent) = fixture();
        store(&parent, "embedded-v1-soldr-daemon-old", 900);
        let current = store(&parent, "embedded-v1-soldr-daemon-new", 5);
        adopt_sibling_store(&paths, &current, Some(LINEAGE)).unwrap();
        assert!(parent.join("embedded-v1-soldr-daemon-old").exists());
        let version = zccache::core::config::versioned_subdir();
        assert_eq!(
            std::fs::metadata(current.join(&version).join("index.bin"))
                .unwrap()
                .len(),
            5
        );
    }
}
