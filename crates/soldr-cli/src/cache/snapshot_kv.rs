//! Single-repo Fjall KV shard export/import for `soldr cache snapshot`
//! (Track 1B / soldr#4705 / soldr#4708).
//!
//! When `<embedded_version_root>/fjall-kv/` exists, `soldr cache snapshot capture`
//! exports ONLY the target repository's Fjall keyspace + caller-referenced
//! `portable_deps` keys via [`FjallMetadataStore::export_repo_snapshot`] into
//! `repo-kv.json` inside the sealed base and PAX `.tar.zst` archive (never
//! serializing unrelated repos from a shared multi-repo cache). On `restore`,
//! `repo-kv.json` is imported back into the target store's Fjall database via
//! [`FjallMetadataStore::import_repo_snapshot`].

use std::io;
use std::path::Path;

use zccache::core::kv_store::{
    FjallMetadataStore, RepoKvImportReceipt, RepoKvSnapshot, FJALL_KV_DIR_NAME,
};

use crate::core::{SoldrError, SoldrPaths};

/// Filename inside a sealed snapshot base (and PAX `.tar.zst` archive) carrying
/// the single-repo Fjall shard export.
pub const REPO_KV_ENTRY_NAME: &str = "repo-kv.json";

/// Summary returned by [`export_repo_kv_shard_to_dir`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RepoKvExportSummary {
    pub repo_depgraph_entries: usize,
    pub repo_artifact_entries: usize,
    pub portable_depgraph_entries: usize,
    pub portable_artifact_entries: usize,
    pub payload_bytes: u64,
}

/// Export ONLY `repo`'s Fjall shard + referenced `portable_deps` keys from the
/// active embedded zccache store into `dest_dir/repo-kv.json`.
///
/// Returns `Ok(None)` when the embedded store has no `<version_root>/fjall-kv/`
/// directory yet (legacy `.bin`-only stores stay backward compatible).
pub fn export_repo_kv_shard_to_dir(
    paths: &SoldrPaths,
    repo: &str,
    dest_dir: &Path,
) -> Result<Option<RepoKvExportSummary>, SoldrError> {
    let kv_dir = crate::zccache_embedded::embedded_version_root(paths).join(FJALL_KV_DIR_NAME);
    if !kv_dir.is_dir() {
        return Ok(None);
    }
    let store = FjallMetadataStore::open_default(&kv_dir)
        .map_err(|err| SoldrError::Other(format!("open Fjall KV store for export: {err}")))?;
    let summary = export_repo_shard_from_store(&store, repo, &[], &[], dest_dir)?;
    Ok(Some(summary))
}

/// Export ONLY `repo`'s shard + explicitly referenced `portable_deps` keys from
/// an already-open [`FjallMetadataStore`] into `dest_dir/repo-kv.json`.
pub fn export_repo_shard_from_store(
    store: &FjallMetadataStore,
    repo: &str,
    referenced_portable_depgraph: &[Vec<u8>],
    referenced_portable_artifacts: &[Vec<u8>],
    dest_dir: &Path,
) -> Result<RepoKvExportSummary, SoldrError> {
    let dg_refs: Vec<&[u8]> = referenced_portable_depgraph
        .iter()
        .map(Vec::as_slice)
        .collect();
    let art_refs: Vec<&[u8]> = referenced_portable_artifacts
        .iter()
        .map(Vec::as_slice)
        .collect();
    let snapshot = store
        .export_repo_snapshot(repo, &dg_refs, &art_refs)
        .map_err(|err| SoldrError::Other(format!("export single-repo Fjall shard: {err}")))?;
    let bytes = serde_json::to_vec(&snapshot)
        .map_err(|err| SoldrError::Other(format!("serialize repo-kv.json: {err}")))?;
    let out_path = dest_dir.join(REPO_KV_ENTRY_NAME);
    write_atomic(&out_path, &bytes)?;
    soldr_platform::fs::permissions::restore_mode(&out_path, Some(0o644))?;
    Ok(RepoKvExportSummary {
        repo_depgraph_entries: snapshot.depgraph_entries.len(),
        repo_artifact_entries: snapshot.artifact_index_entries.len(),
        portable_depgraph_entries: snapshot.portable_depgraph_entries.len(),
        portable_artifact_entries: snapshot.portable_artifact_index_entries.len(),
        payload_bytes: bytes.len() as u64,
    })
}

/// Import `base_dir/repo-kv.json` (if present) into the target embedded store's
/// `<version_root>/fjall-kv/` Fjall database.
pub fn import_repo_kv_shard_from_base(
    paths: &SoldrPaths,
    base_dir: &Path,
) -> Result<Option<RepoKvImportReceipt>, SoldrError> {
    let kv_file = base_dir.join(REPO_KV_ENTRY_NAME);
    if !kv_file.is_file() {
        return Ok(None);
    }
    let kv_dir = crate::zccache_embedded::embedded_version_root(paths).join(FJALL_KV_DIR_NAME);
    let store = FjallMetadataStore::open_default(&kv_dir)
        .map_err(|err| SoldrError::Other(format!("open target Fjall KV store: {err}")))?;
    let receipt = import_repo_shard_into_store(&store, &kv_file)?;
    Ok(Some(receipt))
}

/// Import a `repo-kv.json` file into an already-open [`FjallMetadataStore`] and
/// checkpoint durably so a newly started daemon reads the shard warm.
pub fn import_repo_shard_into_store(
    store: &FjallMetadataStore,
    kv_file: &Path,
) -> Result<RepoKvImportReceipt, SoldrError> {
    let bytes = std::fs::read(kv_file)?;
    let snapshot: RepoKvSnapshot = serde_json::from_slice(&bytes)
        .map_err(|err| SoldrError::Other(format!("decode {}: {err}", kv_file.display())))?;
    let receipt = store
        .import_repo_snapshot(&snapshot)
        .map_err(|err| SoldrError::Other(format!("import single-repo Fjall shard: {err}")))?;
    store
        .sync_durable()
        .map_err(|err| SoldrError::Other(format!("sync imported Fjall shard: {err}")))?;
    Ok(receipt)
}

fn write_atomic(dest: &Path, bytes: &[u8]) -> io::Result<()> {
    let parent = dest
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent)?;
    let mut tmp = kernal_api::fs::TemporaryFileBuilder::new()
        .prefix(".repo-kv-tmp-")
        .in_directory(parent)?;
    io::Write::write_all(&mut tmp, bytes)?;
    tmp.persist(dest).map_err(|err| err.error)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use zccache::core::kv_store::PORTABLE_DEPS_NAMESPACE;

    #[test]
    fn single_repo_shard_export_and_import_isolates_target_repo_and_referenced_portable_deps() {
        let tmp = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
        let src_store = FjallMetadataStore::open_default(&tmp.path().join("src-kv")).unwrap();

        // Populate 3 repos + 2 portable_deps entries (only 1 referenced by repo-a).
        src_store
            .put_depgraph_entry("github.com/forge-ci/repo-a", b"dg-a", b"val-a")
            .unwrap();
        src_store
            .put_artifact_index("github.com/forge-ci/repo-a", b"art-a", b"meta-a")
            .unwrap();
        src_store
            .put_depgraph_entry("github.com/forge-ci/repo-b", b"dg-b", b"secret-b")
            .unwrap();
        src_store
            .put_artifact_index("github.com/forge-ci/repo-b", b"art-b", b"secret-meta-b")
            .unwrap();
        src_store
            .put_depgraph_entry(PORTABLE_DEPS_NAMESPACE, b"serde-dg", b"serde-val")
            .unwrap();
        src_store
            .put_depgraph_entry(PORTABLE_DEPS_NAMESPACE, b"unused-dg", b"unused-val")
            .unwrap();
        src_store
            .put_artifact_index(PORTABLE_DEPS_NAMESPACE, b"serde-art", b"serde-meta")
            .unwrap();
        src_store.sync_durable().unwrap();

        let base_dir = tmp.path().join("sealed-base");
        std::fs::create_dir_all(&base_dir).unwrap();
        let summary = export_repo_shard_from_store(
            &src_store,
            "github.com/forge-ci/repo-a",
            &[b"serde-dg".to_vec()],
            &[b"serde-art".to_vec()],
            &base_dir,
        )
        .expect("export repo-a shard");
        assert_eq!(summary.repo_depgraph_entries, 1);
        assert_eq!(summary.repo_artifact_entries, 1);
        assert_eq!(summary.portable_depgraph_entries, 1);
        assert_eq!(summary.portable_artifact_entries, 1);

        let exported_text =
            std::fs::read_to_string(base_dir.join(REPO_KV_ENTRY_NAME)).expect("repo-kv.json");
        assert!(
            !exported_text.contains("repo-b") && !exported_text.contains("secret-b"),
            "unrelated repo-b must never leak into repo-a snapshot"
        );

        // Import into a brand-new target store and verify isolation.
        let dst_store = FjallMetadataStore::open_default(&tmp.path().join("dst-kv")).unwrap();
        let receipt =
            import_repo_shard_into_store(&dst_store, &base_dir.join(REPO_KV_ENTRY_NAME)).unwrap();
        assert_eq!(receipt.repo_depgraph_entries, 1);
        assert_eq!(receipt.repo_artifact_entries, 1);
        assert_eq!(receipt.portable_depgraph_entries, 1);
        assert_eq!(receipt.portable_artifact_entries, 1);
        assert_eq!(
            dst_store
                .get_depgraph_entry("github.com/forge-ci/repo-a", b"dg-a")
                .unwrap()
                .as_deref(),
            Some(b"val-a".as_slice())
        );
        assert_eq!(
            dst_store
                .get_depgraph_entry(PORTABLE_DEPS_NAMESPACE, b"serde-dg")
                .unwrap()
                .as_deref(),
            Some(b"serde-val".as_slice())
        );
        assert!(
            dst_store
                .get_depgraph_entry("github.com/forge-ci/repo-b", b"dg-b")
                .unwrap()
                .is_none(),
            "repo-b must remain absent in target store"
        );
        assert!(
            dst_store
                .get_depgraph_entry(PORTABLE_DEPS_NAMESPACE, b"unused-dg")
                .unwrap()
                .is_none(),
            "unreferenced portable_deps key must remain absent"
        );
    }
}
