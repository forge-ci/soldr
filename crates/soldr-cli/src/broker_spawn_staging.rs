//! Broker image staging (hardlink, reflink, copy, compare, atomic replace).
//! Split from `broker_spawn.rs`.

use super::*;

/// How the broker image bytes were placed at the temporary staging path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum StagedPlacement {
    /// Same-filesystem hardlink to the source inode (Unix only: `< 0.1 ms`,
    /// zero bytes copied, zero disk usage, no inode `chmod` or `fsync`).
    Hardlink,
    /// Copy-on-write clone (`FICLONE` / `clonefile` / ReFS): independent inode,
    /// zero data bytes copied.
    Reflink,
    /// Streaming byte-for-byte copy fallback (e.g. cross-device `EXDEV`).
    Copy,
}

/// Low-level staging operations, abstracted so fallback order and `fsync`
/// skipping are unit-testable without synthetic cross-device mounts.
trait StageOps {
    fn hard_link(
        &self,
        source: &std::path::Path,
        temporary: &std::path::Path,
    ) -> std::io::Result<()>;
    fn reflink(&self, source: &std::path::Path, temporary: &std::path::Path)
        -> std::io::Result<()>;
    fn copy(
        &self,
        source: &std::path::Path,
        temporary: &std::path::Path,
        checkpoint: &mut dyn FnMut() -> Result<(), String>,
    ) -> Result<std::fs::File, String>;
    fn make_private(&self, path: &std::path::Path) -> std::io::Result<()>;
    fn sync_file(&self, file: &std::fs::File) -> std::io::Result<()>;
    fn sync_path(&self, path: &std::path::Path) -> std::io::Result<()>;
}

struct StdStageOps;

impl StageOps for StdStageOps {
    fn hard_link(
        &self,
        source: &std::path::Path,
        temporary: &std::path::Path,
    ) -> std::io::Result<()> {
        std::fs::hard_link(source, temporary)
    }

    fn reflink(
        &self,
        source: &std::path::Path,
        temporary: &std::path::Path,
    ) -> std::io::Result<()> {
        crate::platform::fs::reflink::reflink_file(source, temporary)
    }

    fn copy(
        &self,
        source: &std::path::Path,
        temporary: &std::path::Path,
        checkpoint: &mut dyn FnMut() -> Result<(), String>,
    ) -> Result<std::fs::File, String> {
        use std::io::{Read as _, Write as _};

        let mut input = std::fs::File::open(source).map_err(|error| error.to_string())?;
        let mut output = std::fs::File::create(temporary).map_err(|error| error.to_string())?;
        let mut buffer = vec![0_u8; 1024 * 1024];
        loop {
            let read = input.read(&mut buffer).map_err(|error| error.to_string())?;
            if read == 0 {
                break;
            }
            output
                .write_all(&buffer[..read])
                .map_err(|error| error.to_string())?;
            checkpoint()?;
        }
        output.flush().map_err(|error| error.to_string())?;
        Ok(output)
    }

    fn make_private(&self, path: &std::path::Path) -> std::io::Result<()> {
        crate::platform::fs::permissions::make_private(path)
    }

    fn sync_file(&self, file: &std::fs::File) -> std::io::Result<()> {
        soldr_platform::durability::sync_file_unless_none(file)
    }

    fn sync_path(&self, path: &std::path::Path) -> std::io::Result<()> {
        let file = if crate::platform::host::facts::os()
            == crate::platform::host::facts::HostOs::Windows
        {
            std::fs::OpenOptions::new().write(true).open(path)?
        } else {
            std::fs::File::open(path)?
        };
        soldr_platform::durability::sync_file_unless_none(&file)
    }
}

/// Skip `fsync()` on throwaway per-test isolated roots (`SOLDR_TEST_ISOLATED=1`,
/// soldr#5685) where staged broker binaries never outlive the test temp dir.
pub(super) fn should_sync_staged_image() -> bool {
    !crate::core::EnvKey::SoldrTestIsolated.flag()
}

/// Stage `source` onto `temporary` using the cheapest safe strategy:
///
/// 1. On Unix (`allow_hardlink == true`), try `hard_link` first (`< 0.1 ms`,
///    zero bytes copied, zero disk usage). An upgrade replacing `source` via
///    `unlink` + `rename` leaves the hardlinked inode intact for the running
///    broker, and `temporary` is published into the already owner-only
///    (`0o700`) broker directory without calling `make_private` (which would
///    mutate `source`'s inode permissions or fail with `EPERM` on a
///    system-installed binary). On Windows, hardlinking is skipped because a
///    running mapped executable locks its shared NTFS file against in-place
///    writes to `source`.
/// 2. Try CoW `reflink` (`FICLONE` / `clonefile` / ReFS), which produces an
///    independent inode with zero data copy. Remove any partial file on error.
/// 3. Fall back to a streaming 1 MiB copy with lease-renewal checkpoints.
fn materialize_staged_image(
    ops: &dyn StageOps,
    source: &std::path::Path,
    temporary: &std::path::Path,
    allow_hardlink: bool,
    sync_required: bool,
    checkpoint: &mut dyn FnMut() -> Result<(), String>,
) -> Result<StagedPlacement, String> {
    if allow_hardlink && ops.hard_link(source, temporary).is_ok() {
        return Ok(StagedPlacement::Hardlink);
    }

    if ops.reflink(source, temporary).is_ok() {
        ops.make_private(temporary)
            .map_err(|error| error.to_string())?;
        if sync_required {
            ops.sync_path(temporary)
                .map_err(|error| error.to_string())?;
        }
        return Ok(StagedPlacement::Reflink);
    }
    let _ = std::fs::remove_file(temporary);

    let output = ops.copy(source, temporary, checkpoint)?;
    ops.make_private(temporary)
        .map_err(|error| error.to_string())?;
    if sync_required {
        ops.sync_file(&output).map_err(|error| error.to_string())?;
    }
    drop(output);
    Ok(StagedPlacement::Copy)
}

pub(super) fn stage_broker_image(
    target: &std::path::Path,
    lease: &crate::broker_lease::BrokerLease,
) -> Result<(), String> {
    let source = std::env::current_exe().map_err(|error| error.to_string())?;
    let source = std::fs::canonicalize(&source).unwrap_or(source);
    if source == target || crate::platform::fs::identity::same_file(&source, target) {
        return lease.renew().map_err(|error| error.to_string());
    }
    let mut next_renew = Instant::now() + Duration::from_secs(1);
    let mut checkpoint = || -> Result<(), String> {
        if Instant::now() >= next_renew {
            lease.renew().map_err(|error| error.to_string())?;
            next_renew = Instant::now() + Duration::from_secs(1);
        }
        Ok(())
    };
    if target.exists() && same_file_contents(&source, target, &mut checkpoint)? {
        return lease.renew().map_err(|error| error.to_string());
    }
    crate::shim_materialize::require_relocatable(&source, "the stable broker image")?;
    let parent = target
        .parent()
        .ok_or_else(|| "stable broker path has no parent".to_string())?;
    std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
    let is_windows =
        crate::platform::host::facts::os() == crate::platform::host::facts::HostOs::Windows;
    let suffix = if is_windows { ".exe" } else { "" };
    let temporary = parent.join(format!(
        ".soldr-broker.stage-{}-{:016x}{suffix}",
        std::process::id(),
        stage_nonce()
    ));
    struct RemoveStagingFile(std::path::PathBuf);
    impl Drop for RemoveStagingFile {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }
    let _remove_staging_file = RemoveStagingFile(temporary.clone());
    let _placement = materialize_staged_image(
        &StdStageOps,
        &source,
        &temporary,
        !is_windows,
        should_sync_staged_image(),
        &mut checkpoint,
    )?;
    #[cfg(debug_assertions)]
    staging_test::pause_after_sync();
    // A blocking flush can outlive the lease. Reacquire only the exact
    // generation and fence the atomic replacement against a contender.
    lease
        .publish_image(|| replace_staged_image(&temporary, target))
        .map_err(|error| error.to_string())?;
    #[cfg(debug_assertions)]
    staging_test::note_publication();
    Ok(())
}

pub(super) fn same_file_contents(
    left: &std::path::Path,
    right: &std::path::Path,
    checkpoint: &mut impl FnMut() -> Result<(), String>,
) -> Result<bool, String> {
    use std::io::Read as _;

    if crate::platform::fs::identity::same_file(left, right) {
        return Ok(true);
    }
    let left_meta = std::fs::metadata(left).map_err(|error| error.to_string())?;
    let right_meta = std::fs::metadata(right).map_err(|error| error.to_string())?;
    if left_meta.len() != right_meta.len() {
        return Ok(false);
    }
    let hash = |path: &std::path::Path,
                checkpoint: &mut dyn FnMut() -> Result<(), String>|
     -> Result<zccache::hash::ContentHash, String> {
        let mut file = std::fs::File::open(path).map_err(|error| error.to_string())?;
        let mut hasher = zccache::hash::StreamHasher::new();
        let mut buffer = vec![0_u8; 1024 * 1024];
        loop {
            let read = file.read(&mut buffer).map_err(|error| error.to_string())?;
            if read == 0 {
                break;
            }
            hasher.update(&buffer[..read]);
            checkpoint()?;
        }
        Ok(hasher.finalize())
    };
    Ok(hash(left, checkpoint)? == hash(right, checkpoint)?)
}

pub(super) fn stage_nonce() -> u64 {
    let mut bytes = [0_u8; 8];
    let _ = kernal_api::random::SecureRandom::fill(&mut bytes);
    u64::from_le_bytes(bytes)
}

pub(super) fn replace_staged_image(
    source: &std::path::Path,
    target: &std::path::Path,
) -> std::io::Result<()> {
    crate::platform::fs::replace::atomic_replace(source, target)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    struct CountingOps {
        allow_hard_link: bool,
        allow_reflink: bool,
        hard_link_calls: AtomicUsize,
        reflink_calls: AtomicUsize,
        copy_calls: AtomicUsize,
        make_private_calls: AtomicUsize,
        sync_file_calls: AtomicUsize,
        sync_path_calls: AtomicUsize,
    }

    impl CountingOps {
        fn new(allow_hard_link: bool, allow_reflink: bool) -> Self {
            Self {
                allow_hard_link,
                allow_reflink,
                hard_link_calls: AtomicUsize::new(0),
                reflink_calls: AtomicUsize::new(0),
                copy_calls: AtomicUsize::new(0),
                make_private_calls: AtomicUsize::new(0),
                sync_file_calls: AtomicUsize::new(0),
                sync_path_calls: AtomicUsize::new(0),
            }
        }
    }

    impl StageOps for CountingOps {
        fn hard_link(
            &self,
            source: &std::path::Path,
            temporary: &std::path::Path,
        ) -> std::io::Result<()> {
            self.hard_link_calls.fetch_add(1, Ordering::Relaxed);
            if self.allow_hard_link {
                std::fs::hard_link(source, temporary)
            } else {
                Err(std::io::Error::new(
                    std::io::ErrorKind::CrossesDevices,
                    "simulated EXDEV",
                ))
            }
        }

        fn reflink(
            &self,
            source: &std::path::Path,
            temporary: &std::path::Path,
        ) -> std::io::Result<()> {
            self.reflink_calls.fetch_add(1, Ordering::Relaxed);
            if self.allow_reflink {
                std::fs::copy(source, temporary).map(|_| ())
            } else {
                // Simulate a partial file left behind by a failed FICLONE.
                let _ = std::fs::write(temporary, b"partial");
                Err(std::io::Error::new(
                    std::io::ErrorKind::CrossesDevices,
                    "simulated reflink EXDEV",
                ))
            }
        }

        fn copy(
            &self,
            source: &std::path::Path,
            temporary: &std::path::Path,
            checkpoint: &mut dyn FnMut() -> Result<(), String>,
        ) -> Result<std::fs::File, String> {
            self.copy_calls.fetch_add(1, Ordering::Relaxed);
            StdStageOps.copy(source, temporary, checkpoint)
        }

        fn make_private(&self, path: &std::path::Path) -> std::io::Result<()> {
            self.make_private_calls.fetch_add(1, Ordering::Relaxed);
            StdStageOps.make_private(path)
        }

        fn sync_file(&self, _file: &std::fs::File) -> std::io::Result<()> {
            self.sync_file_calls.fetch_add(1, Ordering::Relaxed);
            Ok(())
        }

        fn sync_path(&self, _path: &std::path::Path) -> std::io::Result<()> {
            self.sync_path_calls.fetch_add(1, Ordering::Relaxed);
            Ok(())
        }
    }

    #[test]
    fn linux_builds_embed_a_gnu_build_id() {
        if crate::platform::host::facts::os() != crate::platform::host::facts::HostOs::Linux {
            return;
        }
        let build_id = crate::platform::executable::image::current_build_id();
        assert!(
            build_id.as_ref().is_some_and(|bytes| !bytes.is_empty()),
            "Linux soldr-cli builds must embed .note.gnu.build-id (soldr#5685)"
        );
    }

    #[test]
    fn same_fs_unix_staging_uses_hardlink_with_identical_inode_and_preserves_source_mode() {
        if crate::platform::host::facts::os() == crate::platform::host::facts::HostOs::Windows {
            return;
        }
        let dir = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
        let source = dir.path().join("soldr");
        let staged = dir.path().join("broker").join(".stage");
        std::fs::create_dir_all(staged.parent().expect("parent")).expect("mkdir");
        std::fs::write(&source, b"fake-soldr-image").expect("write source");
        crate::platform::fs::permissions::make_executable(&source).expect("chmod 755");
        let mode_before = crate::platform::fs::permissions::mode(&source);

        let ops = CountingOps::new(true, false);
        let placement =
            materialize_staged_image(&ops, &source, &staged, true, true, &mut || Ok(()))
                .expect("hardlink stage");

        assert_eq!(placement, StagedPlacement::Hardlink);
        assert_eq!(ops.hard_link_calls.load(Ordering::Relaxed), 1);
        assert_eq!(ops.reflink_calls.load(Ordering::Relaxed), 0);
        assert_eq!(ops.copy_calls.load(Ordering::Relaxed), 0);
        assert_eq!(ops.make_private_calls.load(Ordering::Relaxed), 0);
        assert_eq!(ops.sync_file_calls.load(Ordering::Relaxed), 0);
        assert_eq!(ops.sync_path_calls.load(Ordering::Relaxed), 0);
        assert!(
            crate::platform::fs::identity::same_file(&source, &staged),
            "same-FS staged image must share source inode"
        );
        assert_eq!(
            crate::platform::fs::permissions::mode(&source),
            mode_before,
            "hardlink staging must not mutate source inode permissions"
        );
        // same_file_contents must short-circuit on identical inodes without scanning.
        let mut checkpoints = 0_usize;
        assert!(same_file_contents(&source, &staged, &mut || {
            checkpoints += 1;
            Ok(())
        })
        .expect("same_file_contents"));
        assert_eq!(checkpoints, 0);
    }

    #[test]
    fn cross_fs_exdev_falls_back_to_copy_and_respects_sync_flag() {
        let dir = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
        let source = dir.path().join("soldr");
        std::fs::write(&source, b"payload-across-fs").expect("write source");

        // Sync enabled (production path)
        let staged_sync = dir.path().join("staged-sync");
        let ops_sync = CountingOps::new(false, false);
        let placement =
            materialize_staged_image(&ops_sync, &source, &staged_sync, true, true, &mut || Ok(()))
                .expect("copy with sync");
        assert_eq!(placement, StagedPlacement::Copy);
        assert_eq!(ops_sync.hard_link_calls.load(Ordering::Relaxed), 1);
        assert_eq!(ops_sync.reflink_calls.load(Ordering::Relaxed), 1);
        assert_eq!(ops_sync.copy_calls.load(Ordering::Relaxed), 1);
        assert_eq!(ops_sync.make_private_calls.load(Ordering::Relaxed), 1);
        assert_eq!(ops_sync.sync_file_calls.load(Ordering::Relaxed), 1);
        assert_eq!(
            std::fs::read(&staged_sync).expect("read staged"),
            b"payload-across-fs"
        );

        // Sync disabled (`SOLDR_TEST_ISOLATED=1`)
        let staged_nosync = dir.path().join("staged-nosync");
        let ops_nosync = CountingOps::new(false, false);
        let placement = materialize_staged_image(
            &ops_nosync,
            &source,
            &staged_nosync,
            true,
            false,
            &mut || Ok(()),
        )
        .expect("copy without sync");
        assert_eq!(placement, StagedPlacement::Copy);
        assert_eq!(ops_nosync.copy_calls.load(Ordering::Relaxed), 1);
        assert_eq!(ops_nosync.make_private_calls.load(Ordering::Relaxed), 1);
        assert_eq!(ops_nosync.sync_file_calls.load(Ordering::Relaxed), 0);
        assert_eq!(
            std::fs::read(&staged_nosync).expect("read staged"),
            b"payload-across-fs"
        );
    }

    #[test]
    fn reflink_fallback_applies_permissions_and_respects_sync_flag() {
        let dir = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
        let source = dir.path().join("soldr");
        std::fs::write(&source, b"reflink-payload").expect("write source");

        let staged_sync = dir.path().join("reflink-sync");
        let ops_sync = CountingOps::new(false, true);
        let placement =
            materialize_staged_image(&ops_sync, &source, &staged_sync, true, true, &mut || Ok(()))
                .expect("reflink with sync");
        assert_eq!(placement, StagedPlacement::Reflink);
        assert_eq!(ops_sync.copy_calls.load(Ordering::Relaxed), 0);
        assert_eq!(ops_sync.make_private_calls.load(Ordering::Relaxed), 1);
        assert_eq!(ops_sync.sync_path_calls.load(Ordering::Relaxed), 1);

        let staged_nosync = dir.path().join("reflink-nosync");
        let ops_nosync = CountingOps::new(false, true);
        let placement = materialize_staged_image(
            &ops_nosync,
            &source,
            &staged_nosync,
            true,
            false,
            &mut || Ok(()),
        )
        .expect("reflink without sync");
        assert_eq!(placement, StagedPlacement::Reflink);
        assert_eq!(ops_nosync.sync_path_calls.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn windows_mode_skips_hardlink_to_avoid_locking_source_executable() {
        let dir = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
        let source = dir.path().join("soldr.exe");
        let staged = dir.path().join("staged.exe");
        std::fs::write(&source, b"windows-image").expect("write source");

        let ops = CountingOps::new(true, false);
        let placement =
            materialize_staged_image(&ops, &source, &staged, false, false, &mut || Ok(()))
                .expect("windows stage");
        assert_eq!(placement, StagedPlacement::Copy);
        assert_eq!(ops.hard_link_calls.load(Ordering::Relaxed), 0);
        assert_eq!(ops.copy_calls.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn isolated_test_env_skips_staged_image_fsync() {
        let _lock = ENV_LOCK.lock().unwrap_or_else(|poison| poison.into_inner());
        {
            let _guard = crate::EnvVarGuard::set(crate::core::EnvKey::SoldrTestIsolated, "1");
            assert!(!should_sync_staged_image());
        }
        {
            let _guard = crate::EnvVarGuard::set(crate::core::EnvKey::SoldrTestIsolated, "0");
            assert!(should_sync_staged_image());
        }
        {
            let _guard = crate::EnvVarGuard::remove(crate::core::EnvKey::SoldrTestIsolated);
            assert!(should_sync_staged_image());
        }
    }
}
