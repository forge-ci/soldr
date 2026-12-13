//! Broker image staging (copy, compare, atomic replace). Split from `broker_spawn.rs`.

use super::*;

pub(super) fn stage_broker_image(
    target: &std::path::Path,
    lease: &crate::broker_lease::BrokerLease,
) -> Result<(), String> {
    use std::io::{Read as _, Write as _};

    let source = std::env::current_exe().map_err(|error| error.to_string())?;
    if source == target {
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
    let suffix =
        if crate::platform::host::facts::os() == crate::platform::host::facts::HostOs::Windows {
            ".exe"
        } else {
            ""
        };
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
    let mut input = std::fs::File::open(&source).map_err(|error| error.to_string())?;
    let mut output = std::fs::File::create(&temporary).map_err(|error| error.to_string())?;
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
    crate::platform::fs::permissions::make_private(&temporary)
        .map_err(|error| error.to_string())?;
    soldr_platform::durability::sync_file_unless_none(&output)
        .map_err(|error| error.to_string())?;
    drop(output);
    drop(input);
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
