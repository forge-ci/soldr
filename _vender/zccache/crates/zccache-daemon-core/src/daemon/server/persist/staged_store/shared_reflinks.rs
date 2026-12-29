//! Verified reflink sources for independently owned staged stores.

use super::materialize::clone_staged_payload;
use super::*;
use crate::core::config::{classify_reflink_error, probe_reflink_domain, ReflinkErrorClass};
use crate::daemon::server::persist::stamp_mtime;
use std::sync::OnceLock;

// 4,096 ordinary slots and 128 large slots bound retained logical bytes
// to 40 GiB. Each local generation keeps its own reference to the extents.
const MIN_SIZE: u64 = 16 * 1024;
const LARGE_SIZE: u64 = 8 * 1024 * 1024;
const MAX_SIZE: u64 = 64 * 1024 * 1024;
const UNSUPPORTED_POOL_CACHE_LIMIT: usize = 4096;

/// Bounded negative cache of `(pool_root, dst_volume)` pairs proven incapable
/// of reflinking (`Adv-2-06`), eliminating repeated double-hashing, shard-dir
/// creation, `tempdir_in`, and doomed `FICLONE` thrash on ext4.
static UNSUPPORTED_POOLS: OnceLock<dashmap::DashMap<(NormalizedPath, u128), ()>> = OnceLock::new();

fn unsupported_pools() -> &'static dashmap::DashMap<(NormalizedPath, u128), ()> {
    UNSUPPORTED_POOLS.get_or_init(dashmap::DashMap::new)
}

fn pool_cache_key(root: &Path, destination: &Path) -> Option<(NormalizedPath, u128)> {
    let dst_parent = destination.parent().unwrap_or(destination);
    let dst_vol = crate::platform::fs::volume::volume_identity_u128(dst_parent)?;
    Some((NormalizedPath::new(root), dst_vol))
}

fn is_pool_unsupported(root: &Path, destination: &Path) -> bool {
    pool_cache_key(root, destination).is_some_and(|key| unsupported_pools().contains_key(&key))
}

fn record_pool_unsupported(root: &Path, destination: &Path) {
    let Some(key) = pool_cache_key(root, destination) else {
        return;
    };
    let cache = unsupported_pools();
    if cache.len() >= UNSUPPORTED_POOL_CACHE_LIMIT {
        cache.clear();
    }
    cache.insert(key, ());
}

pub(super) fn configured_root() -> Option<NormalizedPath> {
    if !cfg!(target_os = "linux") {
        return None;
    }
    let value = std::env::var_os("ZCCACHE_STAGED_REFLINK_DIR")?;
    let root = Path::new(&value);
    root.is_absolute().then(|| root.into())
}

type PayloadDigest = (u64, String, [u8; 32]);

pub(super) struct SharedOutput {
    root: Option<NormalizedPath>,
    candidate: Option<Candidate>,
    verified_digest: Option<PayloadDigest>,
}

impl SharedOutput {
    /// Lazily capture the pool root without hashing `source` yet (`Adv-2-06`).
    /// Hashing and pool access are skipped completely when `mode == COPY` or
    /// when the pool/destination pair cannot reflink (ext4/tmpfs/cross-fs).
    pub(super) fn new(root: Option<&Path>, _source: &StagedSource<'_>) -> Self {
        Self {
            root: root.map(NormalizedPath::new),
            candidate: None,
            verified_digest: None,
        }
    }

    pub(super) fn write(
        &mut self,
        source: &StagedSource<'_>,
        output: &OutputDestination,
        mode: MaterializationMode,
    ) -> io::Result<(bool, u64)> {
        // Adv-2-06: ZCCACHE_MODE=COPY forbids reflinking and probing — skip
        // the shared reflink pool entirely (zero hashing, zero mkdir/tempdir,
        // zero FICLONE).
        if mode != MaterializationMode::Copy {
            if let Some(root) = self.root.clone() {
                let destination = output.as_ref();
                let domain = probe_reflink_domain(root.as_path(), destination);
                if !domain.can_attempt_reflink() {
                    record_pool_unsupported(root.as_path(), destination);
                } else if !is_pool_unsupported(root.as_path(), destination) {
                    self.candidate = Candidate::for_source(root.as_path(), source);
                    if let Some(candidate) = &self.candidate {
                        match candidate.try_reflink(destination) {
                            Ok(Some(digest)) => {
                                self.verified_digest = Some(digest);
                                return Ok((true, 0));
                            }
                            Ok(None) => {}
                            Err(error) => {
                                tracing::debug!(%error, "shared staged reflink skipped");
                                if classify_reflink_error(&error)
                                    == ReflinkErrorClass::VolumeUnsupported
                                {
                                    record_pool_unsupported(root.as_path(), destination);
                                    self.candidate = None;
                                }
                                if destination.exists() {
                                    crate::platform::fs::permissions::make_writable(destination)?;
                                    output.unlink()?;
                                }
                            }
                        }
                    }
                }
            }
        }
        source.write_to(output, mode)
    }

    pub(super) fn finish(self, destination: &Path) -> io::Result<PayloadDigest> {
        if let Some(digest) = self.verified_digest {
            return Ok(digest);
        }
        let digest = digest_file(destination)?;
        if let (Some(root), Some(candidate)) = (self.root.as_ref(), self.candidate.as_ref()) {
            if !is_pool_unsupported(root.as_path(), destination) {
                if let Err(error) = candidate.seed(destination, &digest.2) {
                    tracing::debug!(%error, "shared staged reflink seed skipped");
                    if classify_reflink_error(&error) == ReflinkErrorClass::VolumeUnsupported {
                        record_pool_unsupported(root.as_path(), destination);
                    }
                }
            }
        }
        Ok(digest)
    }
}

struct Candidate {
    entry: NormalizedPath,
    digest: PayloadDigest,
    metadata: fs::Metadata,
}

impl Candidate {
    fn for_source(root: &Path, source: &StagedSource<'_>) -> Option<Self> {
        let StagedSource::Path(source) = source else {
            return None;
        };
        let metadata = fs::metadata(source).ok()?;
        if !(MIN_SIZE..=MAX_SIZE).contains(&metadata.len()) {
            return None;
        }
        let digest = digest_file(source).ok()?;
        if digest.0 != metadata.len() {
            return None;
        }
        let pool = NormalizedPath::new(root).join("staged-reflinks-v1");
        let entry = if digest.0 <= LARGE_SIZE {
            pool.join(&digest.1[..2]).join(&digest.1[2..3])
        } else {
            pool.join("large")
                .join(format!("{:02x}", digest.2[0] & 0x7f))
        };
        Some(Self {
            entry,
            digest,
            metadata,
        })
    }

    /// An existing bucket is only a hint. Verify the private clone against
    /// the current compiler output before using any shared bytes.
    fn try_reflink(&self, destination: &Path) -> io::Result<Option<PayloadDigest>> {
        let matches_size = fs::symlink_metadata(self.entry.as_path())
            .is_ok_and(|meta| meta.is_file() && meta.len() == self.digest.0);
        if !matches_size {
            return Ok(None);
        }
        clone_staged_payload(self.entry.as_path(), destination)?;
        let actual = digest_file(destination)?;
        if actual != self.digest {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "shared reflink digest mismatch",
            ));
        }
        let mtime = kernal_api::platform::fs::FileTime::from_last_modification_time(&self.metadata);
        crate::platform::fs::permissions::make_writable(destination)?;
        stamp_mtime(destination, mtime)?;
        fs::set_permissions(destination, self.metadata.permissions())?;
        Ok(Some(actual))
    }

    /// Seed from a complete local payload, using a clone with no byte-copy
    /// fallback. Atomic replacement keeps readers independent of publishers.
    fn seed(&self, source: &Path, digest: &[u8; 32]) -> io::Result<()> {
        if *digest != self.digest.2 {
            return Ok(());
        }
        let parent = self
            .entry
            .as_path()
            .parent()
            .expect("shared bucket has a parent");
        fs::create_dir_all(parent)?;
        let scratch = tempfile::tempdir_in(parent)?;
        let file = scratch.path().join("payload");
        clone_staged_payload(source, &file)?;
        fs::rename(file, self.entry.as_path())
    }
}

#[cfg(all(test, target_os = "linux", feature = "test-support"))]
mod tests {
    use super::super::publish::persist_staged_generation_with_pool;
    use super::*;
    use crate::audit::{AuditConfig, AuditContext, AuditId, AuditMode};
    use crate::embedded::{
        CompileRequest, HostIdentity, RuntimeHooks, ServiceLimits, ShutdownMode, ZccacheConfig,
        ZccacheService,
    };

    async fn compile_fixture(build: &Path) {
        let source = build.join("fixture.rs");
        fs::write(
            &source,
            "pub static FIXTURE: [u8; 262144] = [79; 262144];\n",
        )
        .unwrap();
        let service = ZccacheService::start(ZccacheConfig {
            host: HostIdentity {
                product: "shared-reflinks-test".into(),
                instance_id: "shared-reflinks".into(),
                workspace_id: "compile-fixture".into(),
            },
            cache_root: build.join("compiler-cache").into(),
            audit: AuditConfig {
                mode: AuditMode::Off,
                ..AuditConfig::default()
            },
            limits: ServiceLimits::default(),
            runtime: RuntimeHooks::default(),
            cancellation: None,
        })
        .await
        .unwrap();
        let result = service
            .compile(CompileRequest {
                audit: AuditContext::new(
                    AuditId::new("shared-reflinks").unwrap(),
                    AuditId::new("compile-fixture").unwrap(),
                ),
                compiler: crate::test_support::find_rustc().expect("fixture requires rustc"),
                args: vec![
                    "--crate-name=fixture".into(),
                    "--crate-type=rlib".into(),
                    "--emit=metadata,link".into(),
                    "--out-dir".into(),
                    build.to_string_lossy().into_owned(),
                    source.to_string_lossy().into_owned(),
                ],
                cwd: build.into(),
                env: Vec::new(),
                stdin: Vec::new(),
            })
            .await
            .unwrap();
        service.shutdown(ShutdownMode::Graceful).await.unwrap();
        assert_eq!(result.exit_code, 0, "{result:?}");
    }

    #[tokio::test]
    async fn perf_repeated_crate_publication_across_slots() {
        let env_root = std::env::var_os("ZCCACHE_REFLINK_E2E_ROOT");
        let disk = match env_root.as_deref() {
            Some(root) => tempfile::tempdir_in(root).unwrap(),
            None => tempfile::tempdir().unwrap(),
        };
        let build = tempfile::tempdir().unwrap();
        compile_fixture(build.path()).await;
        let rlib = build.path().join("libfixture.rlib");
        let rmeta = build.path().join("libfixture.rmeta");
        let rlib_bytes = fs::read(&rlib).unwrap();
        let rmeta_bytes = fs::read(&rmeta).unwrap();
        let sizes = [rlib_bytes.len() as u64, rmeta_bytes.len() as u64];
        let total = sizes.iter().sum::<u64>();
        let small = sizes
            .iter()
            .copied()
            .filter(|&size| size < MIN_SIZE)
            .sum::<u64>();
        assert!((MIN_SIZE..=LARGE_SIZE).contains(&sizes[0]));
        let sources = [StagedSource::Path(&rlib), StagedSource::Path(&rmeta)];
        let key = "8".repeat(64);
        let pool = disk.path().join("pool");
        let publish = |slot: &str, pool: Option<&Path>| {
            persist_staged_generation_with_pool(
                &disk.path().join(slot),
                &key,
                &sources,
                MaterializationMode::Auto,
                pool,
            )
            .unwrap()
        };
        let baseline = publish("baseline-slot-a", None).copy_bytes
            + publish("baseline-slot-b", None).copy_bytes;
        let first = publish("slot-a", Some(&pool));
        let second = publish("slot-b", Some(&pool));
        assert_eq!(baseline, total * 2);
        assert_eq!(first.copy_bytes, total);
        eprintln!(
            "artifact payload bytes copied across two slots: before={baseline}, after={}",
            first.copy_bytes + second.copy_bytes
        );

        let probe = disk.path().join("probe");
        fs::write(&probe, b"probe").unwrap();
        let can_reflink = clone_staged_payload(&probe, &disk.path().join("reflink-probe")).is_ok();
        if can_reflink || env_root.is_some() {
            assert_eq!(second.copy_bytes, small);
            assert!(second.reflink_count >= 1);
        } else {
            assert_eq!(second.copy_bytes, total);
        }

        // A corrupted seed cannot modify the new slot's published bytes.
        let candidate = Candidate::for_source(&pool, &sources[0]).unwrap();
        if can_reflink {
            fs::remove_file(candidate.entry.as_path()).unwrap();
            fs::write(candidate.entry.as_path(), vec![0xba; rlib_bytes.len()]).unwrap();
        }
        let third = publish("slot-c", Some(&pool));
        assert_eq!(
            third.copy_bytes,
            if can_reflink { sizes[0] + small } else { total }
        );
        for slot in ["slot-a", "slot-b", "slot-c"] {
            let paths = load_staged_artifact_paths(&disk.path().join(slot), &key, &sizes)
                .unwrap()
                .unwrap();
            assert_eq!(fs::read(&paths[0]).unwrap(), rlib_bytes);
            assert_eq!(fs::read(&paths[1]).unwrap(), rmeta_bytes);
        }
    }

    /// Adv-2-06: ZCCACHE_MODE=COPY must skip shared_reflinks completely
    /// (zero FICLONE attempts, zero shard directories created in pool), and on
    /// known non-reflink mounts (ext4/tmpfs) AUTO must likewise perform zero
    /// FICLONE attempts and create zero pool directories.
    #[test]
    fn shared_reflinks_skips_copy_mode_and_non_reflink_volumes_without_ficlone() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("payload.rlib");
        fs::write(&src, vec![0x5a_u8; 32 * 1024]).unwrap();
        let pool_copy = dir.path().join("pool-copy");
        let sources = [StagedSource::Path(&src)];
        let key = "7".repeat(64);

        let before_copy = super::materialize::clone_attempt_count();
        let copy_stats = persist_staged_generation_with_pool(
            &dir.path().join("slot-copy"),
            &key,
            &sources,
            MaterializationMode::Copy,
            Some(&pool_copy),
        )
        .unwrap();
        assert_eq!(copy_stats.reflink_count, 0);
        assert_eq!(copy_stats.copy_count, 1);
        assert_eq!(
            super::materialize::clone_attempt_count(),
            before_copy,
            "Adv-2-06: COPY mode must never attempt FICLONE via shared_reflinks"
        );
        assert!(
            !pool_copy.exists(),
            "Adv-2-06: COPY mode must not create shard dirs in shared_reflinks pool"
        );

        // On known non-reflink volumes (ext4/tmpfs), AUTO also skips
        // shared_reflinks completely without attempting FICLONE or creating dirs.
        let pool_ext4 = dir.path().join("pool-ext4");
        let slot_ext4 = dir.path().join("slot-ext4");
        if probe_reflink_domain(&pool_ext4, &slot_ext4)
            == crate::core::config::ReflinkDomain::KnownNonReflink
        {
            let before_ext4 = super::materialize::clone_attempt_count();
            for i in 0..4 {
                let stats = persist_staged_generation_with_pool(
                    &dir.path().join(format!("slot-ext4-{i}")),
                    &key,
                    &sources,
                    MaterializationMode::Auto,
                    Some(&pool_ext4),
                )
                .unwrap();
                assert_eq!(stats.reflink_count, 0);
                assert_eq!(stats.copy_count, 1);
            }
            assert_eq!(
                super::materialize::clone_attempt_count(),
                before_ext4,
                "Adv-2-06: ext4/tmpfs must perform zero FICLONE attempts in shared_reflinks"
            );
            assert!(
                !pool_ext4.exists(),
                "Adv-2-06: ext4/tmpfs must not pollute shared_reflinks pool with empty shard dirs"
            );
        }
    }
}
