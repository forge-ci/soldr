//! Pre-seed rustup's download cache before a toolchain install
//! (soldr#4853). The downloader is `soldr_fetch::fetch::rustup_preseed`;
//! this module decides whether to run it and reports what it did.
//!
//! Callers hold the rustup home lock and run rustup afterwards, unchanged.
//! Nothing here can fail an install.

use crate::core::env::EnvKey;
use crate::core::rustup_home_lock::RustupHomeGuard;
use crate::core::toolchain_homes::ToolchainEnv;
use crate::fetch::rustup_archive_store::{ArchiveStore, DEFAULT_MAX_BYTES};
use crate::fetch::rustup_plan::PlanRequest;
use crate::fetch::rustup_preseed::{preseed_request_blocking, PreseedReport};
use std::path::Path;

/// Whether to pre-seed. An "off" value of `SOLDR_RUSTUP_PRESEED` disables
/// it and an "on" value enables it. Otherwise it is on, except under a
/// test's fake rustup (`SOLDR_TEST_RUSTUP_BIN`): a stub installs nothing, so
/// there is nothing to download for.
pub(crate) fn preseed_enabled(switch: Option<&str>, fake_rustup: bool) -> bool {
    match switch {
        Some(value) if crate::core::is_off_value(value) => false,
        Some(value) if crate::core::flag_value(value) => true,
        _ => !fake_rustup,
    }
}

/// The archive store's byte bound from `SOLDR_RUSTUP_ARCHIVE_CACHE_MAX_MB`:
/// unset or unparsable is the default, `0` means no store.
pub(crate) fn archive_store_max_bytes(value: Option<&str>) -> Option<u64> {
    match value.and_then(|value| value.trim().parse::<u64>().ok()) {
        Some(0) => None,
        Some(megabytes) => Some(megabytes.saturating_mul(1024 * 1024)),
        None => Some(DEFAULT_MAX_BYTES),
    }
}

/// soldr's archive store (soldr#4854): `archives/` and `manifests/` beside
/// the toolchain object store, so it is shared by every root that shares
/// that store.
fn archive_store() -> Option<ArchiveStore> {
    let limit = EnvKey::SoldrRustupArchiveCacheMaxMb.var().ok();
    let max_bytes = archive_store_max_bytes(limit.as_deref())?;
    let paths = crate::core::SoldrPaths::new().ok()?;
    Some(ArchiveStore::new(paths.toolchain_store, max_bytes))
}

/// One line for the user: what was seeded, and each archive left to rustup.
pub(crate) fn report_lines(channel: &str, report: &PreseedReport) -> Vec<String> {
    let mut lines = Vec::new();
    if report.from_store > 0 {
        lines.push(format!(
            "soldr: restored {} archive(s) for {channel} from soldr's archive cache; \
             rustup installs from them",
            report.from_store
        ));
    }
    if report.from_catalogue > 0 {
        lines.push(format!(
            "soldr: placed {} archive(s) for {channel} ({:.0} MiB) from the soldr-toolchain \
             catalogue; rustup installs from them",
            report.from_catalogue,
            report.from_catalogue_bytes as f64 / (1024.0 * 1024.0)
        ));
    }
    for (name, reason) in &report.catalogue_misses {
        lines.push(format!(
            "soldr: rustup origin miss for {name} ({reason}); using the dist server"
        ));
    }
    if report.seeded > 0 {
        lines.push(format!(
            "soldr: pre-fetched {} archive(s) for {channel} ({:.0} MiB); rustup installs from them",
            report.seeded,
            report.seeded_bytes as f64 / (1024.0 * 1024.0)
        ));
    }
    for (name, reason) in &report.failed {
        lines.push(format!(
            "soldr: could not pre-fetch {name}; rustup will download it ({reason})"
        ));
    }
    lines
}

/// Pre-seed `guard.home()/downloads` for `request`. Best effort; requires
/// holding the home lock via `guard` so locked and mutated homes cannot diverge.
pub(crate) fn preseed(guard: &RustupHomeGuard, request: PlanRequest) {
    let switch = EnvKey::SoldrRustupPreseed.var().ok();
    let fake_rustup = crate::core::EnvKey::SoldrTestRustupBin
        .get_os()
        .is_some_and(|value| !value.is_empty());
    if !preseed_enabled(switch.as_deref(), fake_rustup) {
        return;
    }
    let channel = request.channel.clone();
    let dist_server = ToolchainEnv::from_process().explicit_dist_server();
    let quiet = crate::core::quiet::diagnostics_suppressed();
    let store = archive_store();
    let catalogue = crate::fetch::rustup_mirror::Catalogue::from_env();
    match preseed_request_blocking(
        request,
        dist_server,
        guard.home().to_path_buf(),
        store,
        catalogue,
    ) {
        Ok(report) if !quiet => {
            for line in report_lines(&channel, &report) {
                eprintln!("{line}");
            }
        }
        Ok(_) => {}
        Err(error) if !quiet => eprintln!(
            "soldr: no pre-fetch for {channel}; rustup will download the toolchain ({error})"
        ),
        Err(_) => {}
    }
}

/// Whether `rustup_home` already has a toolchain directory for `channel`
/// (`<channel>` or `<channel>-<host>`).
pub(crate) fn channel_dir_exists(rustup_home: &Path, channel: &str) -> bool {
    std::fs::read_dir(rustup_home.join("toolchains"))
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .filter_map(|entry| entry.file_name().into_string().ok())
        .any(|name| {
            name.strip_prefix(channel)
                .is_some_and(|rest| rest.is_empty() || rest.starts_with('-'))
        })
}

/// Before a fresh install, fetch the archives for the whole declared
/// toolchain (profile, components, targets) into the home's download cache.
/// Skipped when the home already has the channel, a read-only lower
/// provides it, or an install is forbidden under test. Best effort; the
/// caller holds the home lock.
pub(crate) fn preseed_declared(
    guard: &RustupHomeGuard,
    channel: &str,
    manifest: &crate::core::RustToolchainManifest,
) {
    if crate::toolchain_lower::lower_toolchain_dir(channel).is_some()
        || crate::core::forbid_toolchain_install_tripwire("pre-fetch").is_err()
    {
        return;
    }
    if channel_dir_exists(guard.home(), channel) {
        return;
    }
    let declared = crate::core::RustToolchainManifest {
        channel: Some(channel.to_string()),
        ..manifest.clone()
    };
    if let Some(request) =
        crate::toolchain_ensure::plan_request(&declared, crate::pyo3_detect::host_triple())
    {
        preseed(guard, request);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_switch_decides_when_set_and_a_fake_rustup_turns_the_default_off() {
        assert!(preseed_enabled(None, false));
        assert!(!preseed_enabled(None, true));
        assert!(!preseed_enabled(Some(" "), true));
        for off in ["0", "off", "false", "no"] {
            assert!(!preseed_enabled(Some(off), false), "{off}");
        }
        // Neither on nor off: the default applies.
        assert!(preseed_enabled(Some("nonsense"), false));
        assert!(!preseed_enabled(Some("nonsense"), true));
        for on in ["1", "on", "true"] {
            assert!(preseed_enabled(Some(on), true), "{on}");
        }
    }

    #[test]
    fn the_archive_store_bound_defaults_and_zero_disables_it() {
        assert_eq!(archive_store_max_bytes(None), Some(DEFAULT_MAX_BYTES));
        assert_eq!(
            archive_store_max_bytes(Some("junk")),
            Some(DEFAULT_MAX_BYTES)
        );
        assert_eq!(archive_store_max_bytes(Some("0")), None);
        assert_eq!(
            archive_store_max_bytes(Some(" 512 ")),
            Some(512 * 1024 * 1024)
        );
    }

    #[test]
    fn a_channel_directory_is_matched_by_name_or_name_and_host() {
        let home = kernal_api::fs::TemporaryDirectory::new().unwrap();
        assert!(!channel_dir_exists(home.path(), "1.90.0"));
        let toolchains = home.path().join("toolchains");
        std::fs::create_dir_all(toolchains.join("1.90.0-x86_64-unknown-linux-gnu")).unwrap();
        std::fs::create_dir_all(toolchains.join("nightly-2026-08-15-x86_64-unknown-linux-gnu"))
            .unwrap();
        assert!(channel_dir_exists(home.path(), "1.90.0"));
        assert!(channel_dir_exists(home.path(), "nightly-2026-08-15"));
        assert!(!channel_dir_exists(home.path(), "1.90"));
        assert!(!channel_dir_exists(home.path(), "nightly-2026-08-1"));
    }

    #[test]
    fn the_report_names_what_was_seeded_and_what_was_left_to_rustup() {
        let report = PreseedReport {
            seeded: 2,
            seeded_bytes: 3 * 1024 * 1024,
            from_store: 4,
            already_present: 1,
            failed: vec![("rust-std.tar.xz".to_string(), "HTTP 404".to_string())],
            ..PreseedReport::default()
        };
        let lines = report_lines("nightly-2026-08-15", &report);
        assert_eq!(lines.len(), 3);
        assert!(lines[0].contains("restored 4 archive(s)"));
        assert!(lines[1].contains("2 archive(s) for nightly-2026-08-15 (3 MiB)"));
        assert!(lines[2].contains("rust-std.tar.xz") && lines[2].contains("HTTP 404"));
        assert!(report_lines("x", &PreseedReport::default()).is_empty());
    }
}
