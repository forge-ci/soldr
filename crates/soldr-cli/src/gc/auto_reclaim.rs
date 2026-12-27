fn nightly_toolchain_available() -> bool {
    let mut command = crate::core::tools::rustup::Rustup::ambient()
        .render_request(crate::core::tools::rustup::Request::ToolchainList);
    let Ok(output) = crate::platform::wait::output_for(&mut command, crate::platform::wait::PROBE)
    else {
        return false;
    };
    if !output.status.success() {
        return false;
    }
    crate::core::tools::rustup::parse_toolchain_list(&String::from_utf8_lossy(&output.stdout))
        .iter()
        .any(|tc| tc.matches_channel("nightly"))
}

/// Enumerate every soldr-owned path for the auto-GC orchestrator.
/// Synchronous last-chance reclaim, run when the disk watchdog is about
/// to abort a build (soldr#2134).
///
/// The reclaim mechanism already existed and already worked — the
/// reporter watched it free 118 GiB — but it lives in the detached,
/// five-minute-throttled sweeper, so it ran *after* the build had
/// already failed. The developer ate a failed command for a condition
/// soldr was about to resolve on its own.
///
/// This runs the **same** Tier-2 pass with the same guards, floors and
/// ordering, so nothing becomes eligible for deletion that was not
/// already eligible; the only change is that it happens in time to
/// matter. Returns bytes reclaimed.
///
/// Targets on other volumes are excluded (they cannot help), as is the
/// target directory of the build being blocked — deleting the cache the
/// current command is about to populate is the single most expensive
/// choice available, and it is the one the reporter actually observed.
pub(crate) fn reclaim_target_dirs_for_block(build_volume: &std::path::Path) -> u64 {
    use crate::cache_lib::auto_gc::{AutoGcPathKind, VolumeProbe};

    let Ok(paths) = SoldrPaths::new() else {
        return 0;
    };
    if auto_gc_env_disabled() {
        return 0;
    }
    let Ok(config) = paths.load_config() else {
        return 0;
    };
    if !config.auto_gc.enabled {
        return 0;
    }
    let probe = SystemVolumeProbe;
    let Some(build_key) = probe.volume_key(build_volume) else {
        return 0;
    };
    let (validated, _) = crate::cache_lib::auto_gc::validate_config(&config.auto_gc);
    // soldr#4227 / #4489 §3: query the precomputed SQLite pressure shortlist
    // directly with zero filesystem walks, excluding the blocked build's own
    // tree and respecting per-target `.cargo-lock` probes.
    let pressure = super::pressure::run_pressure_reclaim_for_volume(
        &paths,
        super::pressure::VolumePressureRequest {
            volume_key: &build_key,
            probe_path: build_volume,
            log_path: None,
            exclude_tree: Some(build_volume.to_path_buf()),
        },
        &validated,
        &probe,
        &probe,
    );
    if pressure.reclaimed_bytes > 0 {
        return pressure.reclaimed_bytes;
    }
    let targets: Vec<std::path::PathBuf> = enumerate_auto_gc_paths(&paths)
        .into_iter()
        .filter(|entry| matches!(entry.kind, AutoGcPathKind::WorkspaceTarget))
        .map(|entry| entry.path)
        .filter(|path| !is_same_build_tree(path, build_volume))
        .filter(|path| probe.volume_key(path).as_deref() == Some(build_key.as_str()))
        .collect();
    if targets.is_empty() {
        return 0;
    }
    run_soldr_target_purge_background(&paths, &targets, Vec::new(), validated.min_age_secs, None)
        .reclaimed
}

/// Whether `candidate` is the build's own `target/` (or contains it).
///
/// The watchdog probes the target dir when it exists and the project
/// CWD when it does not, so both containment directions matter.
fn is_same_build_tree(candidate: &std::path::Path, build_volume: &std::path::Path) -> bool {
    candidate == build_volume
        || build_volume.starts_with(candidate)
        || candidate.starts_with(build_volume)
}

fn enumerate_auto_gc_paths(paths: &SoldrPaths) -> Vec<crate::cache_lib::auto_gc::AutoGcPath> {
    let mut out: Vec<crate::cache_lib::auto_gc::AutoGcPath> = Vec::new();
    if let Some(cargo_home) = crate::core::resolve_cargo_home() {
        out.push(crate::cache_lib::auto_gc::AutoGcPath {
            kind: crate::cache_lib::auto_gc::AutoGcPathKind::CargoHome,
            path: cargo_home,
        });
    }
    if let Some(rustup_home) = crate::core::resolve_rustup_home() {
        out.push(crate::cache_lib::auto_gc::AutoGcPath {
            kind: crate::cache_lib::auto_gc::AutoGcPathKind::RustupHome,
            path: rustup_home,
        });
    }
    out.push(crate::cache_lib::auto_gc::AutoGcPath {
        kind: crate::cache_lib::auto_gc::AutoGcPathKind::SoldrCache,
        path: paths.cache.clone(),
    });
    // soldr#4579: account for managed SDKs and singleton broker image copies
    // in volume grouping and quota headroom calculations.
    let sdk_root = paths.shared_tools_root.join("sdk");
    if sdk_root.exists() {
        out.push(crate::cache_lib::auto_gc::AutoGcPath {
            kind: crate::cache_lib::auto_gc::AutoGcPathKind::SoldrSdk,
            path: sdk_root,
        });
    }
    let broker_root = crate::daemon::service_definition::broker_owned_paths().root;
    if broker_root.exists() {
        out.push(crate::cache_lib::auto_gc::AutoGcPath {
            kind: crate::cache_lib::auto_gc::AutoGcPathKind::BrokerCopies,
            path: broker_root,
        });
    }
    if let Ok(rows) = super::daemon_registry_rows(paths) {
        for row in rows {
            if row.path.exists() {
                out.push(crate::cache_lib::auto_gc::AutoGcPath {
                    kind: crate::cache_lib::auto_gc::AutoGcPathKind::WorkspaceTarget,
                    path: row.path,
                });
            }
        }
    }
    out
}

/// System volume probe — Windows uses the drive letter (`C`, `D`),
/// Unix uses the device id from `stat()`. Falls back to the canonical
/// path's root component when neither is available.
struct SystemVolumeProbe;

/// Volume probe that layers Soldr's configured `max_total_gb` quota headroom
/// (accounting for cache, targets, SDKs, and broker copies) onto physical
/// volume free space (soldr#4579).
struct QuotaAwareVolumeProbe {
    max_total_gb: u64,
    accounted_paths: Vec<crate::cache_lib::auto_gc::AutoGcPath>,
}

impl QuotaAwareVolumeProbe {
    fn new(max_total_gb: u64, accounted_paths: Vec<crate::cache_lib::auto_gc::AutoGcPath>) -> Self {
        Self {
            max_total_gb,
            accounted_paths,
        }
    }

    fn accounted_usage_on_volume(&self, volume_key: &str) -> u64 {
        use crate::cache_lib::auto_gc::VolumeProbe as _;
        self.accounted_paths
            .iter()
            .filter(|entry| entry.kind.counts_toward_quota())
            .filter(|entry| {
                SystemVolumeProbe.volume_key(&entry.path).as_deref() == Some(volume_key)
            })
            .map(|entry| crate::cache_lib::target_registry::directory_size(&entry.path))
            .fold(0u64, u64::saturating_add)
    }
}

impl crate::cache_lib::auto_gc::DiskFreeProbe for QuotaAwareVolumeProbe {
    fn free_bytes(&self, path: &std::path::Path) -> Option<u64> {
        SystemVolumeProbe.free_bytes(path)
    }

    fn capacity_bytes(&self, path: &std::path::Path) -> Option<u64> {
        SystemVolumeProbe.capacity_bytes(path)
    }

    fn quota_headroom_bytes(&self, path: &std::path::Path) -> Option<u64> {
        if self.max_total_gb == 0 {
            return None;
        }
        use crate::cache_lib::auto_gc::VolumeProbe as _;
        let key = SystemVolumeProbe.volume_key(path)?;
        let used = self.accounted_usage_on_volume(&key);
        crate::cache_lib::auto_gc::quota_headroom_for_usage(self.max_total_gb, used)
    }
}

impl crate::cache_lib::auto_gc::VolumeProbe for QuotaAwareVolumeProbe {
    fn volume_key(&self, path: &std::path::Path) -> Option<String> {
        SystemVolumeProbe.volume_key(path)
    }
}

impl crate::cache_lib::auto_gc::DiskFreeProbe for SystemVolumeProbe {
    fn free_bytes(&self, path: &std::path::Path) -> Option<u64> {
        let probe = existing_filesystem_probe_path(path);
        available_space(&probe).ok()
    }

    fn capacity_bytes(&self, path: &std::path::Path) -> Option<u64> {
        kernal_api::platform::resources::total_space(&existing_filesystem_probe_path(path)).ok()
    }
}

impl crate::cache_lib::auto_gc::VolumeProbe for SystemVolumeProbe {
    fn volume_key(&self, path: &std::path::Path) -> Option<String> {
        let probe = existing_filesystem_probe_path(path);
        volume_key_for_path(&probe)
    }
}

fn volume_key_for_path(path: &std::path::Path) -> Option<String> {
    crate::platform::fs::volume::identity(path)
}

pub(super) fn append_auto_gc_log_line(
    log_path: &std::path::Path,
    line: &str,
) -> std::io::Result<()> {
    if let Some(parent) = log_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(log_path)?;
    use std::io::Write as _;
    writeln!(file, "{ts} {line}")?;
    Ok(())
}

fn rotate_auto_gc_log_if_needed(log_path: &std::path::Path, max_bytes: u64) -> std::io::Result<()> {
    let meta = match std::fs::metadata(log_path) {
        Ok(m) => m,
        Err(_) => return Ok(()),
    };
    if meta.len() < max_bytes {
        return Ok(());
    }
    let archive = log_path.with_extension("log.old");
    let _ = std::fs::remove_file(&archive);
    std::fs::rename(log_path, &archive)?;
    Ok(())
}
